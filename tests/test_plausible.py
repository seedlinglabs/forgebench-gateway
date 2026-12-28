"""Real usage is never refused as impossible, whatever a request brings in from outside its body."""

import unittest

from forgebench_gateway.request_limits import BODY_LENGTH
from forgebench_gateway.providers import plausible, unit_execution
from forgebench_gateway.providers.execution import CHAT, Call, Outcome
from forgebench_gateway.standalone_minute_limits import actual_tokens

TEXT = {"model": "m", "max_tokens": 100, "messages": [{"role": "user", "content": "Hi"}]}


class CeilingTest(unittest.TestCase):
    def setUp(self):
        token = BODY_LENGTH.set(1000)
        self.addCleanup(BODY_LENGTH.reset, token)

    def verdict(self, prompt, completion, path=CHAT, **fields):
        call = Call.from_request(path, "m", "openai", False, {**TEXT, **fields})
        usage = {"prompt_tokens": prompt, "completion_tokens": completion, "total_tokens": prompt + completion}
        outcome = plausible.checked(call, Outcome("complete", usage, 200))
        self.assertEqual(outcome.implausible, outcome.usage_unverified)
        self.assertEqual(actual_tokens(call, outcome), None if outcome.implausible else prompt + completion)
        return not outcome.implausible

    def test_text_is_bounded_by_the_body_and_the_limit(self):
        self.assertTrue(self.verdict(100_000, 120_000))  # A large system prompt, and reasoning that ignores the limit.
        self.assertFalse(self.verdict(200_000, 5))
        self.assertFalse(self.verdict(5, 200_000))
        self.assertTrue(self.verdict(5, 1_000_000, n=8, max_tokens=128_000))
        self.assertTrue(self.verdict(5, 1_000_000, max_tokens=None))
        self.assertFalse(self.verdict(5, 2**30, max_tokens=None))

    def test_input_from_outside_the_body_is_not_bounded_by_it(self):
        def user(*parts):
            return {"messages": [{"role": "user", "content": list(parts)}]}

        page = {"type": "document", "source": {"type": "url", "url": "https://example.com/a.pdf"}}
        for fields in (
            user({"type": "image_url", "image_url": {"url": "https://example.com/a.png"}}),
            user({"type": "file", "file": {"file_id": "f"}}),
            user({"type": "input_audio", "input_audio": {"data": "", "format": "wav"}}),
            user(page), user({"type": "tool_result", "tool_use_id": "t", "content": [page]}),
            {"tools": [{"type": "web_search_20250305", "name": "web_search"}]}, {"tools": [{"googleSearch": {}}]},
            {"web_search_options": {}}, {"model": "gpt-4o-search-preview"}, {"mcp_servers": [{"url": "x"}]},
        ):
            with self.subTest(fields):
                self.assertTrue(self.verdict(5_000_000, 200_000, **fields))
                self.assertFalse(self.verdict(2**40, 5, **fields))
        tools = [{"type": "function", "function": {"name": "f"}}, {"name": "f", "input_schema": {}}]
        self.assertFalse(self.verdict(5_000_000, 5, tools=tools, **user({"type": "text", "text": "Hi"})))

    def test_without_a_known_body_only_the_highest_ceiling_applies(self):
        BODY_LENGTH.set(None)
        self.assertTrue(self.verdict(5_000_000, 5))
        self.assertFalse(self.verdict(2**25, 5))

    def test_embeddings(self):
        for text in ("a" * 9000, "\u0436" * 9000, "\u6f22" * 9000, [[5] * 9000]):
            call = unit_execution._request("openai", "/v1/embeddings", {"model": "m", "input": text}, "m")
            for count, accepted in ((27_000, True), (2**40, False), (2**70, False)):
                outcome = unit_execution._outcome(
                    call, "complete", 200, {"usage": {"prompt_tokens": count, "total_tokens": count}},
                )
                self.assertEqual((outcome.implausible, outcome.usage_unverified), (not accepted, not accepted))


if __name__ == "__main__":
    unittest.main()
