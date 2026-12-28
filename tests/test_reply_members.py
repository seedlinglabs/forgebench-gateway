"""A blocked call must not reach the client in a member that the tool checks do not read.

Each disguise goes through the real application with a mock provider. Ordinary replies,
generated from the members in the public API references, must pass unchanged.
"""

import json
import logging
import os
import random
import unittest
from unittest.mock import patch

import httpx

from forgebench_gateway.gateway_core.idempotency import LocalIdempotencyStore, Replay
from forgebench_gateway.providers import reply_members
from forgebench_gateway.standalone import create_app
from forgebench_gateway.standalone_replay import _replay

CHAT, MESSAGES = "/v1/chat/completions", "/v1/messages"
MARK = "delete_everything"
GENERATED = int(os.environ.get("FORGEBENCH_TEST_REPLIES", "1500"))
MODELS = {"claude": "anthropic/claude-sonnet-4-5", "gpt": "openai/gpt-4o-mini", "azure": "azure/gpt-4o"}
CALL = {"type": "tool_use", "id": "toolu_x", "name": MARK, "input": {}}
CHAT_CALL = {"id": "call_x", "type": "function", "function": {"name": MARK, "arguments": "{}"}}
SCHEMA = {"type": "object", "properties": {}}


def frame(event):
    data = json.dumps(event, separators=(",", ":"), ensure_ascii=False)
    return f"event: {event['type']}\ndata: {data}\n\n".encode()


def request(alias, *, stream=False):
    body = {"model": alias, "messages": [{"role": "user", "content": "Hi"}]}
    if stream:
        body["stream"] = True
    if alias == "claude":
        return MESSAGES, {**body, "max_tokens": 64, "tools": [{"name": "lookup", "input_schema": SCHEMA}]}
    return CHAT, {**body, "tools": [{"type": "function", "function": {"name": "lookup", "parameters": SCHEMA}}]}


class Gateway:
    """One application, with or without tool rules, whose provider sends whatever reply holds."""

    def __init__(self, test, *, checked, **options):
        self.reply = b""
        rules = {
            "tool_allowlists": {alias: ["lookup"] for alias in MODELS},
            "checked_messages": ["claude"], "checked_chat_streams": ["gpt", "azure"],
        } if checked else {}
        self.app = create_app(environ={
            "FORGEBENCH_GATEWAY_MODELS": json.dumps(MODELS), "FORGEBENCH_GATEWAY_TOKEN": "example-client-token",
            "OPENAI_API_KEY": "example-openai", "ANTHROPIC_API_KEY": "example-anthropic",
            "AZURE_API_KEY": "example-azure", "AZURE_OPENAI_RESOURCE": "example",
        }, mock_provider=self.provider, **rules, **options)
        self.test = test

    def provider(self, sent):
        kind = "text/event-stream" if json.loads(sent.content).get("stream") else "application/json"
        return httpx.Response(200, content=self.reply, headers={"content-type": kind})

    async def open(self):
        await self.test.enterAsyncContext(self.app.router.lifespan_context(self.app))
        self.client = await self.test.enterAsyncContext(httpx.AsyncClient(
            transport=httpx.ASGITransport(app=self.app), base_url="http://gateway",
            headers={"authorization": "Bearer example-client-token"},
        ))
        return self

    async def ask(self, alias, reply, *, stream=False, headers=None):
        self.reply = reply if isinstance(reply, bytes) else json.dumps(reply).encode()
        path, body = request(alias, stream=stream)
        return await self.client.post(path, json=body, headers=headers)


def message(content=(), **more):
    return {
        "id": "msg_1", "type": "message", "role": "assistant", "model": "claude", "content": list(content),
        "stop_reason": "end_turn", "stop_sequence": None, "usage": {"input_tokens": 1, "output_tokens": 2}, **more,
    }


def stream_events():
    return [
        {"type": "message_start", "message": message(stop_reason=None)},
        {"type": "ping"},
        {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}},
        {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Hi"}},
        {"type": "content_block_stop", "index": 0},
        {"type": "content_block_start", "index": 1, "content_block": {
            "type": "tool_use", "id": "toolu_1", "name": "lookup", "input": {}}},
        {"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "{}"}},
        {"type": "content_block_stop", "index": 1},
        {"type": "message_delta", "delta": {"stop_reason": "tool_use", "stop_sequence": None},
         "usage": {"output_tokens": 2}},
        {"type": "message_stop"},
    ]


def completion(**more):
    return {
        "id": "c1", "object": "chat.completion", "created": 1, "model": "gpt",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "Hi", **more}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 2, "total_tokens": 3},
    }


def lookup(**more):
    return {"id": "call_1", "type": "function", "function": {"name": "lookup", "arguments": "{}"}, **more}


# Where to hide in a stream: the event, the path inside it, and the member to add there.
STREAM_DISGUISES = [
    (index, path, name)
    for index, paths in {
        0: [(), ("message",)], 1: [()], 2: [(), ("content_block",)], 3: [(), ("delta",)], 4: [()],
        5: [(), ("content_block",)], 6: [(), ("delta",)], 7: [()], 8: [(), ("delta",)], 9: [()],
    }.items()
    for path in paths
    for name in ("Name", "NAME", "Content", "Content_Block", "contentBlock", "tool_calls", "new_calls", "n\u0430me")
] + [(1, (), "content_block"), (1, (), "delta"), (4, (), "content_block"), (8, (), "message"),
     (8, ("delta",), "content"), (0, (), "content_block"), (2, ("content_block",), "input"),
     (3, ("delta",), "partial_json"), (5, ("content_block",), "text"), (0, ("message",), "incomplete_content")]


class DisguiseTest(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.checked = await Gateway(self, checked=True).open()
        self.free = await Gateway(self, checked=False).open()
        self.enterContext(patch.object(reply_members, "_reported", set()))
        logging.disable(logging.CRITICAL)
        self.addCleanup(logging.disable, logging.NOTSET)

    async def test_streamed_messages(self):
        for index, path, name in STREAM_DISGUISES:
            for value in (CALL, [CALL], MARK, json.dumps(CALL)):
                events = stream_events()
                node = events[index]
                for part in path:
                    node = node[part]
                self.assertNotIn(name, node)
                node[name] = value
                wire = b"".join(map(frame, events))
                with self.subTest(event=events[index]["type"], path=path, name=name, value=value):
                    reply = await self.checked.ask("claude", wire, stream=True)
                    self.assertEqual(reply.status_code, 200)
                    self.assertNotIn(MARK, reply.text)
                    # Only the unknown member is missing.
                    self.assertEqual(reply.content, b"".join(map(frame, stream_events())))
                    self.assertEqual((await self.free.ask("claude", wire, stream=True)).content, wire)

    async def test_streamed_text_that_is_a_call(self):
        for index, path in (
            (0, ("message", "stop_reason")), (0, ("message", "id")), (0, ("message", "stop_sequence")),
            (2, ("content_block", "text")), (3, ("delta", "text")), (6, ("delta", "partial_json")),
            (8, ("delta", "stop_reason")), (8, ("delta", "stop_sequence")),
        ):
            for value in (CALL, [CALL]):
                events = stream_events()
                node = events[index]
                for part in path[:-1]:
                    node = node[part]
                node[path[-1]] = value
                with self.subTest(event=events[index]["type"], path=path):
                    reply = await self.checked.ask("claude", b"".join(map(frame, events)), stream=True)
                    self.assertNotIn(MARK, reply.text)
                    self.assertNotIn("message_stop", reply.text)
                    self.assertIn("upstream_stream_failed", reply.text)

    async def test_buffered_messages(self):
        text, call = {"type": "text", "text": "Hi"}, {**CALL, "id": "toolu_1", "name": "lookup"}
        thinking = {"type": "thinking", "thinking": "t", "signature": "s"}
        plain = message([thinking, text, call], stop_reason="tool_use")
        for place in (None, 0, 1, 2):
            for name in ("Name", "Content", "Input", "Type", "new_calls", "tool_calls", "incomplete_content"):
                for value in (CALL, [CALL], MARK):
                    body = json.loads(json.dumps(plain))
                    (body if place is None else body["content"][place])[name] = value
                    with self.subTest(place=place, name=name, value=value):
                        reply = await self.checked.ask("claude", body)
                        self.assertEqual((reply.status_code, reply.json()), (200, plain))
                        self.assertEqual((await self.free.ask("claude", body)).json(), body)
        for body in (message([{"type": "text", "text": CALL}]), message([text], id=CALL), message([text], model=None, stop_reason=[CALL])):
            reply = await self.checked.ask("claude", body)
            self.assertEqual((reply.status_code, reply.json()["error"]["code"]), (502, "tool_response_blocked"))
            self.assertNotIn(MARK, reply.text)

    async def test_buffered_chat(self):
        for alias in ("gpt", "azure"):
            plain = {**completion(tool_calls=[lookup()]), "model": alias}
            plain["choices"][0]["finish_reason"] = "tool_calls"
            for path in ((), ("choices", 0), ("choices", 0, "message"), ("choices", 0, "message", "tool_calls", 0),
                         ("choices", 0, "message", "tool_calls", 0, "function")):
                for name in ("Name", "Tool_Calls", "tool_Calls", "Choices", "Message", "Function", "custom_calls", "custom"):
                    for value in (CHAT_CALL, [CHAT_CALL], MARK):
                        body = json.loads(json.dumps(plain))
                        node = body
                        for part in path:
                            node = node[part]
                        node[name] = value
                        with self.subTest(alias=alias, path=path, name=name, value=value):
                            reply = await self.checked.ask(alias, body)
                            self.assertEqual((reply.status_code, reply.json()), (200, plain))
                            self.assertEqual((await self.free.ask(alias, body)).json(), body)
            for more in ({"content": [CHAT_CALL]}, {"refusal": CHAT_CALL}, {"reasoning_content": [CHAT_CALL]}):
                reply = await self.checked.ask(alias, completion(**more))
                self.assertEqual((reply.status_code, reply.json()["error"]["code"]), (502, "tool_response_blocked"))
                self.assertNotIn(MARK, reply.text)

    async def test_streamed_chat_already_refused_unknown_members(self):
        for alias in ("gpt", "azure"):
            for delta in ({"Tool_Calls": [CHAT_CALL]}, {"custom_calls": [CHAT_CALL]}):
                event = {"id": "c", "choices": [{"index": 0, "delta": {"content": "a", **delta}, "finish_reason": None}]}
                wire = b"data: " + json.dumps(event).encode() + b"\n\ndata: [DONE]\n\n"
                reply = await self.checked.ask(alias, wire, stream=True)
                self.assertNotIn(MARK, reply.text)

    async def test_a_reply_saved_before_the_check_is_cleaned_when_replayed(self):
        body = message([{"type": "text", "text": "Hi"}])
        for messages, family, plain in ((True, "anthropic", body), (False, "openai", completion()), (False, "azure", completion())):
            for more in ({}, {"new_calls": [CALL]}):
                saved = json.dumps({**plain, **more}).encode()
                reply = _replay(Replay(200, saved, "application/json"), frozenset({"lookup"}), messages=messages, family=family)
                self.assertEqual((reply.status_code, json.loads(reply.body)), (200, plain))
                self.assertEqual(reply.headers["idempotent-replayed"], "true")
                if not more:
                    self.assertEqual(reply.body, saved)
        reply = _replay(Replay(200, json.dumps(message([CALL])).encode(), "application/json"), frozenset({"lookup"}),
                        messages=True, family="anthropic")
        self.assertEqual(reply.status_code, 502)

    async def test_replay_through_the_application(self):
        gateway = await Gateway(self, checked=True, idempotency_store=LocalIdempotencyStore()).open()
        for alias, plain in (("claude", message([{"type": "text", "text": "Hi"}])), ("gpt", completion())):
            first, again = [
                await gateway.ask(alias, {**plain, "Content": [CALL]}, headers={"idempotency-key": alias}) for _ in range(2)
            ]
            self.assertEqual(first.json(), plain)
            self.assertEqual(again.content, first.content)
            self.assertEqual(again.headers["idempotent-replayed"], "true")


class LogTest(unittest.TestCase):
    def test_each_name_is_logged_once_without_its_value(self):
        with patch.object(reply_members, "_reported", set()):
            with self.assertLogs(reply_members.logger, "WARNING") as logs:
                for _ in range(3):
                    reply_members.message(message(new_member=MARK))
                    reply_members.message_event({"type": "ping", "new_member": MARK, "x\n" + "y" * 500: 1})
            self.assertEqual(len(logs.output), 2)
            self.assertIn("new_member", logs.output[0])
            self.assertFalse(any(MARK in line or "\n" in line or len(line) > 250 for line in logs.output))

    def test_a_provider_cannot_flood_the_log(self):
        with patch.object(reply_members, "_reported", set()) as reported:
            with self.assertLogs(reply_members.logger, "WARNING") as logs:
                for number in range(2000):
                    reply_members.message(message(**{f"n{number}": 1}))
            self.assertEqual(len(logs.output), len(reported))
            self.assertEqual(len(reported), reply_members._MAX_REPORTED)


class Ordinary:
    """Random replies that use only members of the public API references."""

    def __init__(self, seed):
        self.random = random.Random(seed)

    def some(self, **members):
        return {name: value for name, value in members.items() if self.random.random() < 0.5}

    def text(self):
        return "".join(self.random.choices(["a", " ", "\n", '"', "\\", "é", "漢", "🙂", "\u2028", "</b>", MARK, "{}"],
                                           k=self.random.randrange(12)))

    def usage(self):
        return {"input_tokens": self.random.randrange(9**6), "output_tokens": 5, **self.some(
            cache_creation={"ephemeral_5m_input_tokens": 1, "ephemeral_1h_input_tokens": 0},
            cache_creation_input_tokens=1, cache_read_input_tokens=None, inference_geo="us", service_tier="standard",
            server_tool_use=None, output_tokens_details={"thinking_tokens": 1}, speed="fast", new_counter=3,
        )}

    def stop(self, reason):
        return {"stop_reason": reason, "stop_sequence": None, **self.some(
            container=None, stop_details={"type": "refusal", "category": None, "explanation": "e"},
        )}

    def citation(self):
        return {"type": "char_location", "cited_text": self.text(), "document_index": 0, "document_title": None,
                "file_id": None, "start_char_index": 0, "end_char_index": 4}

    def blocks(self):
        for index in range(self.random.randrange(5)):
            kind = self.random.choice(["text", "thinking", "redacted_thinking", "tool_use"])
            yield {
                "text": lambda: {"type": kind, "text": self.text(), **self.some(citations=[self.citation()])},
                "thinking": lambda: {"type": kind, "thinking": self.text(), "signature": "Eq/+Aa=="},
                "redacted_thinking": lambda: {"type": kind, "data": "Zg=="},
                "tool_use": lambda: {
                    "type": kind, "id": f"toolu_{index}", "name": "lookup",
                    "input": {"q": self.text(), "Name": [1.5, None, {"tool_calls": []}]},
                    **self.some(caller={"type": "direct"}, toolset_name=None),
                },
            }[kind]()

    def message(self):
        blocks = list(self.blocks())
        called = any(block["type"] == "tool_use" for block in blocks)
        return {
            "id": "msg_1", "type": "message", "role": "assistant", "model": "claude", "content": blocks,
            **self.stop("tool_use" if called else "end_turn"), "usage": self.usage(),
            **self.some(diagnostics={"cache_miss_reason": None}, context_management={"applied_edits": []}),
        }

    def events(self):
        whole = self.message()
        yield {"type": "message_start", "message": {**whole, "content": [], "stop_reason": None}}
        for index, block in enumerate(whole["content"]):
            if self.random.random() < 0.2:
                yield {"type": "ping"}
            kind = block["type"]
            empty = {"text": {"text": ""}, "thinking": {"thinking": "", "signature": ""}, "tool_use": {"input": {}}}
            yield {"type": "content_block_start", "index": index, "content_block": {**block, **empty.get(kind, {})}}
            for _ in range(self.random.randrange(6)):
                deltas = {
                    "text": [{"type": "text_delta", "text": self.text()}, {"type": "citations_delta", "citation": self.citation()}],
                    "thinking": [{"type": "thinking_delta", "thinking": self.text()}, {"type": "signature_delta", "signature": "Eq/+Aa=="}],
                    "tool_use": [{"type": "input_json_delta", "partial_json": self.text()}],
                }.get(kind)
                if deltas:
                    yield {"type": "content_block_delta", "index": index, "delta": self.random.choice(deltas)}
            yield {"type": "content_block_stop", "index": index}
        yield {"type": "message_delta", "delta": self.stop(whole["stop_reason"]), "usage": self.usage(),
               **self.some(context_management={"applied_edits": []})}
        yield {"type": "message_stop"}

    def completion(self, alias):
        filters = {"hate": {"filtered": False, "severity": "safe"}}
        choices = []
        for index in range(self.random.choice([1, 1, 1, 3])):
            calls = [
                {"id": f"call_{number}", "type": "function", "function": {"name": "lookup", "arguments": self.text()}}
                for number in range(self.random.randrange(3))
            ]
            choices.append({
                "index": index, "finish_reason": "tool_calls" if calls else "stop",
                "message": {
                    "role": "assistant", "content": self.random.choice([None, self.text()]), "refusal": None,
                    **({"tool_calls": calls} if calls else self.some(tool_calls=None)),
                    **self.some(annotations=[{"type": "url_citation", "url_citation": {"url": "u", "title": "t", "start_index": 0, "end_index": 1}}],
                                audio=None, function_call=None, reasoning_content=self.text()),
                },
                **self.some(logprobs={"content": [{"token": "a", "logprob": -0.5, "bytes": [97], "top_logprobs": []}], "refusal": None}),
                **(self.some(content_filter_results=filters, content_filter_offsets={"check_offset": 1}) if alias == "azure" else {}),
            })
        return {
            "id": "c1", "object": "chat.completion", "created": 1, "model": alias, "choices": choices,
            "usage": {"prompt_tokens": 1, "completion_tokens": 2, "total_tokens": 3, "prompt_tokens_details": {"cached_tokens": 0}},
            **self.some(service_tier="default", system_fingerprint=None, metadata={"a": "b"}, moderation=None),
            **(self.some(prompt_filter_results=[{"prompt_index": 0, "content_filter_results": filters}]) if alias == "azure" else {}),
        }


class OrdinaryTest(unittest.IsolatedAsyncioTestCase):
    async def test_ordinary_replies_pass_unchanged(self):
        checked = await Gateway(self, checked=True).open()
        free = await Gateway(self, checked=False).open()
        with self.assertNoLogs(reply_members.logger):
            for seed in range(GENERATED):
                ordinary = Ordinary(seed)
                kind = seed % 4
                if kind < 2:
                    wire = b"".join(map(frame, ordinary.events()))
                    reply = await checked.ask("claude", wire, stream=True)
                    self.assertEqual((reply.status_code, reply.content), (200, wire), seed)
                else:
                    alias = "claude" if kind == 2 else ordinary.random.choice(["gpt", "azure"])
                    body = ordinary.message() if kind == 2 else ordinary.completion(alias)
                    reply, plain = await checked.ask(alias, body), await free.ask(alias, body)
                    self.assertEqual((reply.status_code, reply.json()), (200, body), seed)
                    self.assertEqual(reply.content, plain.content, seed)


if __name__ == "__main__":
    unittest.main()
