"""The order of a stream's events decides what a client gets and pays, never how reads grouped them."""

import itertools
import json
import random
import re
import unittest

import httpx

from forgebench_gateway.gateway_core.budget import MemoryBudget
from forgebench_gateway.gateway_core.client_keys import ClientAccess, MemoryClientKeys
from forgebench_gateway.gateway_core.text_pricing import TextRates, scoped_text_budget_admit
from forgebench_gateway.standalone import create_app

MODELS = {
    "plain": "openai/gpt-4o-mini", "checked": "openai/gpt-4o-mini", "translated": "openai/gpt-4o-mini",
    "gemini": "gemini/gemini-2.5-flash", "claude": "anthropic/claude-sonnet-4-5",
}


def data(value):
    return b"data: " + (value if type(value) is bytes else json.dumps(value).encode()) + b"\n\n"


def chat(delta, finish=None):
    choice = {"index": 0, "delta": delta, "finish_reason": finish}
    return data({"id": "c", "object": "chat.completion.chunk", "created": 1, "model": "gpt-4o-mini", "choices": [choice]})


def call(name):
    function = {"name": name, "arguments": "{}"}
    return chat({"tool_calls": [{"index": 0, "id": "x", "type": "function", "function": function}]})


def gemini(text, **fields):
    candidate = {"index": 0, "content": {"role": "model", "parts": [{"text": text}]}, **fields}
    usage = {"promptTokenCount": 5, "candidatesTokenCount": 3, "totalTokenCount": 8}
    return data({"candidates": [candidate], "responseId": "r", **({"usageMetadata": usage} if fields else {})})


def event(kind, **fields):
    return f"event: {kind}\n".encode() + data({"type": kind, **fields})


USAGE = {"prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8}
START = {"id": "m", "type": "message", "role": "assistant", "model": "c", "content": [], "stop_reason": None,
         "stop_sequence": None, "usage": {"input_tokens": 5, "output_tokens": 1}}
CHAT = {
    "role": chat({"role": "assistant"}), "text": chat({"content": "a"}), "call": call("f"), "other call": call("g"),
    "stop": chat({}, "stop"), "usage": data({"model": "gpt-4o-mini", "choices": [], "usage": USAGE}),
    "done": data(b"[DONE]"), "error": data({"error": {"message": "x"}}), "odd": data({"choices": 1}),
    "escaped error": data(b'{"\\u0065rror":{"message":"x"}}'), "broken": data(b"{no"), "comment": b": hi\n\n",
}
GEMINI = {
    "text": gemini("a"), "stop": gemini("b", finishReason="STOP"), "error": data({"error": {"code": 503}}),
    "broken": data(b"{no"), "odd": data({"candidates": 1}),
}
CLAUDE = {
    "start": event("message_start", message=START), "ping": event("ping"),
    "block": event("content_block_start", index=0, content_block={"type": "text", "text": ""}),
    "text": event("content_block_delta", index=0, delta={"type": "text_delta", "text": "a"}),
    "end": event("content_block_stop", index=0), "stop": event("message_stop"), "broken": data(b"{no"),
    "usage": event("message_delta", delta={"stop_reason": "end_turn"}, usage={"output_tokens": 3}),
    "error": event("error", error={"type": "overloaded_error", "message": "x"}),
}
KINDS = {"gemini": (GEMINI, ["text", "text", "stop"]),
         "claude": (CLAUDE, ["start", "block", "text", "end", "usage", "stop"])}


class EventOrderTest(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        keys = MemoryClientKeys()
        keys.register("k", ClientAccess("a", frozenset(MODELS)))
        self.store = MemoryBudget(10**12)
        numbers = itertools.count()
        prices = {tuple(target.split("/")): TextRates(2, 8) for target in MODELS.values()}

        async def provider(request):
            async def body():
                for read in self.reads:
                    yield read
            return httpx.Response(200, content=body(), headers={"content-type": "text/event-stream"})

        app = create_app(
            environ={"FORGEBENCH_GATEWAY_MODELS": json.dumps(MODELS), "OPENAI_API_KEY": "o", "ANTHROPIC_API_KEY": "a",
                     "GEMINI_API_KEY": "g"},
            client_keys=keys, mock_provider=provider, messages_via_chat=["translated"],
            tool_allowlists={"checked": ["f"]}, checked_chat_streams=["checked"],
            client_admit=scoped_text_budget_admit({"a": self.store}, prices, lambda _: str(next(numbers))),
        )
        await self.enterAsyncContext(app.router.lifespan_context(app))
        self.client = await self.enterAsyncContext(httpx.AsyncClient(
            transport=httpx.ASGITransport(app=app, raise_app_exceptions=False), base_url="http://gateway",
            headers={"x-api-key": "k"},
        ))

    async def result(self, model, reads):
        self.reads = reads
        body = {"model": model, "stream": True, "max_tokens": 50, "messages": [{"role": "user", "content": "hi"}]}
        path = "/v1/chat/completions"
        if model in ("claude", "translated"):
            path = "/v1/messages"
        elif model == "checked":
            body["tools"] = [{"type": "function", "function": {"name": "f", "parameters": {"type": "object"}}}]
        response = await self.client.post(path, json=body)
        text = re.sub(r'(chatcmpl-|msg_|call_)[0-9a-f-]+|"created": ?\d+', "", response.text)
        return response.status_code, text, list(self.store._entries.values())[-1][1]

    async def test_reads_never_matter(self):
        rng = random.Random(1)
        for _ in range(400):
            model = rng.choice(list(MODELS))
            events, names = KINDS.get(model, (CHAT, ["role", "text", "stop", "usage", "done"]))
            names = list(names)
            for _ in range(rng.randrange(3)):
                names.insert(rng.randrange(len(names) + 1), rng.choice(list(events)))
            reads = [events[name] for name in names]
            whole = b"".join(reads)
            cuts = [0, *sorted(rng.sample(range(1, len(whole)), 4)), len(whole)]
            expected = await self.result(model, reads)
            for grouped in ([whole], [whole[i:j] for i, j in itertools.pairwise(cuts)]):
                with self.subTest(model=model, names=names, reads=len(grouped)):
                    self.assertEqual(await self.result(model, grouped), expected)

    async def test_usage_counts_only_before_the_break(self):
        for names, charge in (
            (["role", "text", "stop", "usage", "odd"], 34), (["role", "text", "odd", "stop", "usage", "done"], None),
            (["role", "text", "stop", "usage", "done"], 34),
        ):
            with self.subTest(names):
                _, text, actual = await self.result("plain", [b"".join(CHAT[name] for name in names)])
                self.assertEqual(actual, charge)
                self.assertIn('"content":"a"', text.replace(": ", ":"))

    async def test_an_escaped_error_name_is_an_error(self):
        status, _, actual = await self.result("plain", [CHAT["escaped error"], CHAT["done"]])
        self.assertEqual((status, actual), (502, None))


if __name__ == "__main__":
    unittest.main()
