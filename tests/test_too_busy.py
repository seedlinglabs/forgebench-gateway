"""A provider that is too busy to start bills nothing. Its hold ends at once, everything else keeps it."""

import json
import unittest
from datetime import datetime, timezone
from pathlib import Path
from tempfile import TemporaryDirectory
from uuid import uuid4

import httpx
from test_settlement import LIMIT, LedgerCase, Valkey, holds

from forgebench_gateway.gateway_core.budget import MemoryBudget
from forgebench_gateway.gateway_core.budget_policy import budget_hooks, provision_budget_db
from forgebench_gateway.gateway_core.client_keys import ClientAccess, MemoryClientKeys
from forgebench_gateway.gateway_core.idempotency import LocalIdempotencyStore
from forgebench_gateway.gateway_core.rate_limit import MinuteLimiter
from forgebench_gateway.gateway_core.text_pricing import TextRates, scoped_text_budget_admit
from forgebench_gateway.gateway_core.valkey_budget import provision_month
from forgebench_gateway.gateway_core.valkey_policy import configure
from forgebench_gateway.standalone import create_app

CHAT, MESSAGES, RESPONSES = "/v1/chat/completions", "/v1/messages", "/v1/responses"
HI = [{"role": "user", "content": "Hi"}]
BODIES = {
    CHAT: {"model": "chat", "messages": HI, "max_tokens": 9}, MESSAGES: {"model": "claude", "messages": HI, "max_tokens": 9},
    RESPONSES: {"model": "chat", "input": "Hi", "max_output_tokens": 9}, "/v1/embeddings": {"model": "embed", "input": "Hi"},
}
MODELS = {
    "chat": "openai/gpt-4o-mini", "claude": "anthropic/claude-sonnet-4-5", "embed": "openai/text-embedding-3-small",
    "other": "cohere/command-r-plus-08-2024",
}
PRICES = {tuple(name.split("/")): TextRates(1, 1) for name in MODELS.values() if "embedding" not in name}
UNITS = {("openai", "text-embedding-3-small"): 1}
STORES = ("memory", "sqlite", "valkey", "valkey with allowances")
OPENAI = {"message": "Slow down.", "type": "requests", "param": None, "code": "rate_limit_exceeded"}
OVERLOADED = {"message": "Busy.", "type": "service_unavailable_error", "param": None, "code": "server_is_overloaded"}
ANTHROPIC = {"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}, "request_id": "req_1"}


def answer(path):
    if path == MESSAGES:
        return {"id": "m", "type": "message", "role": "assistant", "model": "m", "stop_reason": "end_turn",
                "content": [{"type": "text", "text": "Hi"}], "usage": {"input_tokens": 4, "output_tokens": 3}}
    if path == RESPONSES:
        return {"id": "r", "object": "response", "status": "completed", "model": "m", "output": [], "error": None,
                "usage": {"input_tokens": 4, "output_tokens": 3, "total_tokens": 7}}
    if path == CHAT:
        return {"id": "c", "object": "chat.completion", "created": 1, "model": "m",
                "choices": [{"index": 0, "finish_reason": "stop", "message": {"role": "assistant", "content": "Hi"}}],
                "usage": {"prompt_tokens": 4, "completion_tokens": 3, "total_tokens": 7}}
    return {"object": "list", "model": "m", "data": [{"object": "embedding", "index": 0, "embedding": [1.0]}],
            "usage": {"prompt_tokens": 1, "total_tokens": 1}}


class TooBusyTest(LedgerCase):
    lifespan = None

    async def asyncTearDown(self):
        await self.stop()

    async def stop(self):
        if self.lifespan is not None:
            lifespan, self.lifespan = self.lifespan, None
            await self.api.aclose()
            await lifespan.__aexit__(None, None, None)

    async def start(self, store, *, models=MODELS, **options):
        await self.stop()
        self.store, self.replies, self.calls = store, [], 0
        if store == "memory":
            self.budget = MemoryBudget(LIMIT)
            hooks = dict(client_admit=scoped_text_budget_admit({"a": self.budget}, PRICES, lambda _: uuid4().hex))
        elif store == "sqlite":
            limits = {"a": {"daily": LIMIT, "monthly": LIMIT}}
            admit, units = budget_hooks(self.path, limits, {}, {}, PRICES, UNITS, ledger_id=self.ledger)
            hooks = dict(client_admit=admit, client_unit_admit=units)
        else:
            self.valkey = Valkey()
            await provision_month(self.valkey, "test", datetime.now(timezone.utc).strftime("%Y-%m"))
            hooks = {"_owned_valkey_client": self.valkey}
            hooks |= configure(
                self.valkey, "test", {"a": {"daily": LIMIT}}, {}, {}, PRICES, UNITS, set(), allowances="with" in store,
            )
        keys = MemoryClientKeys()
        keys.register("key", ClientAccess("a", frozenset(models)))
        app = create_app(
            environ={"FORGEBENCH_GATEWAY_MODELS": json.dumps(models), "OPENAI_API_KEY": "provider-key",
                     "ANTHROPIC_API_KEY": "provider-key", "COHERE_API_KEY": "provider-key", "FORGEBENCH_DEPLOYMENT_KEY_A": "key-one",
                     "FORGEBENCH_DEPLOYMENT_KEY_B": "key-two"},
            client_keys=keys, mock_provider=self.provider, idempotency_store=LocalIdempotencyStore(), **hooks, **options,
        )
        self.lifespan = app.router.lifespan_context(app)
        await self.lifespan.__aenter__()
        self.api = httpx.AsyncClient(
            transport=httpx.ASGITransport(app=app), base_url="http://gateway", headers={"Authorization": "Bearer key"},
        )

    def provider(self, request):
        self.calls += 1
        reply = self.replies.pop(0) if self.replies else answer(request.url.path)
        if isinstance(reply, Exception):
            raise reply
        if isinstance(reply, dict):
            return httpx.Response(200, json=reply)
        status, body = reply
        content = body if isinstance(body, bytes) else json.dumps(body).encode()
        return httpx.Response(status, content=content, headers={
            "x-request-id": "req_" + "5" * 32, "content-type": "application/json"})

    async def money(self):
        """Money that is spent, and money that is held for a call without a known price."""
        if self.store == "memory":
            balance = await self.budget.snapshot()
            return balance.committed, balance.held
        if self.store == "valkey with allowances":  # Its idle allowance is held too, for no call.
            return None
        rows = holds(self.path) if self.store == "sqlite" else self.valkey.ledger.attempts()
        return sum(a or 0 for _, a in rows.values()), sum(e for e, a in rows.values() if a is None)

    async def test_a_busy_provider_costs_nothing_in_any_store(self):
        cases = [
            (CHAT, (429, {"error": OPENAI})), (CHAT, (503, {"error": OVERLOADED})), (RESPONSES, (429, {"error": OPENAI})),
            (RESPONSES, (503, {"error": OVERLOADED})), (MESSAGES, (529, ANTHROPIC)), (MESSAGES, (429, ANTHROPIC)),
        ]
        for store in STORES:
            for path, reply in [*cases, *([("/v1/embeddings", (429, {"error": OPENAI}))] if store != "memory" else [])]:
                for stream in (False, True) if path != "/v1/embeddings" else (None,):
                    with self.subTest(store=store, path=path, status=reply[0], stream=stream):
                        folder = TemporaryDirectory()
                        self.addCleanup(folder.cleanup)
                        if store == "sqlite":
                            self.path = Path(folder.name).resolve() / "spend.db"
                            self.ledger = provision_budget_db(self.path)
                        await self.start(store)
                        self.replies = [reply]
                        body = BODIES[path] if stream is None else {**BODIES[path], "stream": stream}
                        with self.assertLogs("forgebench_gateway.gateway_core.budget", "WARNING") as logs:
                            busy = await self.api.post(path, json=body, headers={"Idempotency-Key": "k"} if path == CHAT and not stream else {})
                        self.assertEqual((busy.status_code, self.calls), (reply[0], 1), busy.text)
                        self.assertRegex(logs.output[0], rf"Budget hold \S+ is released. .* answered {reply[0]}")
                        if store != "memory" and path != MESSAGES:  # Only the policy's stores keep provider IDs.
                            self.assertIn("req_" + "5" * 32, logs.output[0])
                        if store != "valkey with allowances":
                            self.assertEqual(await self.money(), (0, 0))
                        if stream:
                            continue
                        good = await self.api.post(path, json=body, headers={"Idempotency-Key": "k"} if path == CHAT else {})
                        self.assertEqual((good.status_code, self.calls), (200, 2), good.text)
                        if store != "valkey with allowances":
                            self.assertEqual(await self.money(), (1 if path == "/v1/embeddings" else 7, 0))

    async def test_an_allowance_gets_its_money_back(self):
        await self.start("valkey with allowances")
        for _ in range(3):
            self.replies = [(429, {"error": OPENAI})]
            await self.api.post(CHAT, json=BODIES[CHAT])
        self.replies = [(500, {"error": OPENAI})]
        await self.api.post(CHAT, json=BODIES[CHAT])
        await self.api.post(CHAT, json=BODIES[CHAT])
        # Closing the app returns idle money and names what stays open.
        await self.stop()
        rows = self.valkey.ledger.attempts()
        self.assertEqual(sum(a or 0 for _, a in rows.values()), 7)
        self.assertEqual(len([a for _, a in rows.values() if a is None]), 1)

    async def test_everything_else_keeps_the_hold(self):
        lost = httpx.ReadError("Connection reset")
        event = b'data: {"error":{"message":"Busy","code":"server_is_overloaded"}}\n\n'
        for path, reply in (
            *((CHAT, (status, {"error": OVERLOADED})) for status in (400, 401, 408, 500, 502, 504)),
            (CHAT, (503, {"error": OPENAI})), (CHAT, (503, {"error": {"message": "server_is_overloaded"}})),
            (CHAT, (503, b"<html>server_is_overloaded</html>")), (CHAT, (429, b"<html>busy</html>")),
            (CHAT, (429, b'{"error":{"message":"Cut')), (CHAT, (429, {"error": OPENAI, "usage": {"prompt_tokens": 4}})),
            (CHAT, (429, {"error": {**OPENAI, "x": [{"usageMetadata": {}}]}})), (CHAT, lost),
            (MESSAGES, (503, {"error": OVERLOADED})), (MESSAGES, (500, ANTHROPIC)),
        ):
            with self.subTest(path=path, reply=reply):
                await self.start("memory")
                self.replies = [reply]
                await self.api.post(path, json=BODIES[path])
                spent, held = await self.money()
                self.assertEqual((spent, held > 0, self.calls), (0, True, 1))
        await self.start("memory")
        self.replies = [(200, event)]
        await self.api.post(CHAT, json={**BODIES[CHAT], "stream": True})
        self.assertGreater((await self.money())[1], 0)

    async def test_the_overload_code_counts_only_from_openai(self):
        await self.start("memory")
        self.replies = [(503, {"error": OVERLOADED})]
        self.assertEqual((await self.api.post(CHAT, json={**BODIES[CHAT], "model": "other"})).status_code, 503)
        self.assertGreater((await self.money())[1], 0)
        await self.start("memory")
        self.replies = [(429, {"message": "Busy"})]
        await self.api.post(CHAT, json={**BODIES[CHAT], "model": "other"})
        self.assertEqual(await self.money(), (0, 0))

    async def test_an_idempotency_key_is_free_again_only_if_nothing_ran(self):
        for reply, status in (((429, {"error": OPENAI}), 200), ((500, {"error": OPENAI}), 409)):
            await self.start("memory")
            self.replies = [reply]
            headers = {"Idempotency-Key": "k"}
            await self.api.post(CHAT, json=BODIES[CHAT], headers=headers)
            again = await self.api.post(CHAT, json=BODIES[CHAT], headers=headers)
            self.assertEqual((again.status_code, self.calls), (status, 2 if status == 200 else 1), again.text)

    async def test_each_attempt_of_a_pool_stands_alone(self):
        pool = {"chat": {"model": "openai/gpt-4o-mini", "retry_on_429": True, "strategy": "round_robin",
                         "deployments": [{"key_env": name} for name in ("FORGEBENCH_DEPLOYMENT_KEY_A", "FORGEBENCH_DEPLOYMENT_KEY_B")]}}
        for second, expected, again in (
            (None, (7, 0), 200), ((429, {"error": OPENAI}), (0, 0), 200), ((500, {"error": OPENAI}), (0, True), 409),
        ):
            with self.subTest(second=second):
                await self.start("memory", models=pool)
                self.replies = [(429, {"error": OPENAI}), *([second] if second else [])]
                headers = {"Idempotency-Key": "k"}
                await self.api.post(CHAT, json=BODIES[CHAT], headers=headers)
                self.assertEqual(self.calls, 2)
                spent, held = await self.money()
                self.assertEqual((spent, bool(held)), (expected[0], bool(expected[1])))
                self.replies = []
                reply = await self.api.post(CHAT, json=BODIES[CHAT], headers=headers)
                self.assertEqual((reply.status_code, self.calls), (again, 2 if second is None or again == 409 else 3))

    async def test_the_minute_gets_its_tokens_back_but_counts_the_request(self):
        with TemporaryDirectory() as folder:
            for limiter, statuses in ((MinuteLimiter(tpm=25), [429, 429, 200]), (MinuteLimiter(rpm=2), [429, 429, 429])):
                await self.start(
                    "memory", client_limits={"a": limiter}, compose_client_limits=True,
                    client_limits_db=str(Path(folder).resolve() / f"{statuses[-1]}.db"),
                )
                self.replies = [(429, {"error": OPENAI})] * 2
                got = [(await self.api.post(CHAT, json=BODIES[CHAT])).status_code for _ in statuses]
                self.assertEqual((got, self.calls), (statuses, 3 if statuses[-1] == 200 else 2))


if __name__ == "__main__":
    unittest.main()
