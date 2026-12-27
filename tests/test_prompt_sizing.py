"""Sizing of assistant content replayed as Chat history."""

import json
import unittest

from forgebench_gateway.gateway_core.tokens import render_json
from forgebench_gateway.prompt_sizing import (
    claude_media_sizes, has_cache_control, prompt_bound, token_sizes, usage_from_messages,
)


class HistoryTest(unittest.TestCase):
    def test_signatures_and_redacted_data_count_toward_the_ceiling(self):
        parts = [
            {"type": "refusal", "refusal": "désolé", "cache_control": {"type": "ephemeral"}},
            {"type": "thinking", "thinking": "判断", "signature": "abc"},
            {"type": "redacted_thinking", "data": "defg"},
        ]
        messages = [{"role": "assistant", "content": parts}]
        text = [{"role": "assistant", "content": [
            {"type": "text", "text": "désolé"},
            {"type": "text", "text": "判断"},
        ]}]
        prompt, _, bound = token_sizes(messages)
        self.assertEqual(prompt, usage_from_messages(text))
        self.assertEqual(usage_from_messages(messages), prompt)
        self.assertEqual(bound, prompt_bound(messages))
        self.assertTrue(bound.cache_writes)
        self.assertEqual(bound.for_model(None), prompt_bound(text).text + 7)

    def test_unknown_or_malformed_parts_have_no_token_ceiling(self):
        for part in [
            {"type": "thinking", "thinking": "ok", "signature": []},
            {"type": "redacted_thinking"},
            {"type": "refusal", "refusal": 123},
            {"type": ["text"]},
        ]:
            with self.subTest(part=part):
                self.assertTrue(prompt_bound([{"content": [part]}]).unbounded)


class RenderedJsonTest(unittest.TestCase):
    def test_rendering_matches_json_dumps(self):
        for value in [
            {"é": ["\x7f\n\u2028", 1.5, True, None, 10**30, float("nan")]}, [], "text", 1, {1: b"x"}, [{"a": {}}],
        ]:
            with self.subTest(value=value):
                self.assertEqual(render_json(value), json.dumps(value, default=str, ensure_ascii=False))
        cycle = []
        cycle.append(cycle)
        with self.assertRaisesRegex(ValueError, "Circular"):
            render_json(cycle)

    def test_repeated_tools_are_sized_by_exact_value(self):
        def tools(default):
            return [{"type": "function", "function": {"name": "f", "parameters": {"default": default}}}]

        # Equal in Python, but rendered with different lengths.
        for default in (1, True, 1.0, 1, True, 1.0):
            with self.subTest(default=default):
                bound = prompt_bound([], {"tools": tools(default)})
                self.assertEqual(bound.text, 1024 + len(json.dumps(tools(default))))

    def test_cache_control_is_found_wherever_it_can_appear(self):
        mark = {"cache_control": None}
        text = {"type": "text", "text": '"cache_control"'}
        call = {"id": "a", "type": "function", "function": {"name": "f", "arguments": '{"cache_control":1}'}}
        for messages, extra, expected in [
            ([{"role": "user", "content": [text]}], None, False),
            ([{"role": "assistant", "content": "", "tool_calls": [call]}], {"tools": [text]}, False),
            ([{"role": "user", "content": "", **mark}], None, True),
            ([{"role": "user", "content": [{**text, **mark}]}], None, True),
            ([{"role": "user", "content": [{"type": "text", "text": [mark]}]}], None, True),
            ([{"role": "user", "content": [[mark]]}], None, True),
            ([{"role": "assistant", "content": "", "tool_calls": [{**call, **mark}]}], None, True),
            ([{"role": "user", "content": "", "x": [mark]}], None, True),
            ([], {"tools": [{"function": mark}]}, True),
            ([], {"response_format": mark}, True),
            ([], {"metadata": [mark]}, True),
            ([], mark, True),
        ]:
            with self.subTest(messages=messages, extra=extra):
                self.assertEqual(prompt_bound(messages, extra).cache_writes, expected)
                self.assertEqual(has_cache_control(messages, extra), expected)

    def test_media_is_found_at_every_level(self):
        image = {"type": "image", "source": {}}
        text = {"type": "text", "text": "hi"}
        for content, images in [
            ("hi", 0), ([text], 0), ([image, text], 1), ([text, image], 1), (image, 1),
            ([{"type": "tool_result", "content": [text, image]}], 1),
            ([{"type": "tool_result", "content": image}], 1),
            ([{"type": "tool_result", "content": [{"type": "tool_result", "content": [image]}]}, image], 2),
            ([{"type": ["image"], "content": [image]}], 1),
            ([{"type": "tool_use", "input": {"content": [image]}}], 0),
        ]:
            with self.subTest(content=content):
                messages = [{"role": "user", "content": content}]
                self.assertEqual(claude_media_sizes(token_sizes([]), {}, messages)[2].images, images)
