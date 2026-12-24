"""Sizing of assistant content replayed as Chat history."""

import unittest

from forgebench_gateway.prompt_sizing import prompt_bound, token_sizes, usage_from_messages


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
