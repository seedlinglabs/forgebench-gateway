"""Translation of ordinary and unusual Chat turns for OpenAI."""

import copy
import unittest

from forgebench_gateway.providers.direct_chat import chat_request
from forgebench_gateway.providers.openai_chat import HandBack, _message, _strip_key, replay_message


def build(messages, **extra):
    return chat_request("openai", "gpt-4o-mini", {"model": "m", "messages": messages, **extra}, stream=False)[1]


class ChatRequestTest(unittest.TestCase):
    def test_messages_match_the_general_translation(self):
        mark = {"cache_control": {"type": "ephemeral"}}
        text = {"type": "text", "text": "hi"}
        function = {"name": "f", "arguments": "{}"}
        call = {"id": "a", "type": "function", "function": function}
        messages = [
            {"role": "user", "content": "hi"},
            {"role": "developer", "content": "hi", "name": "x"},
            {"role": "user", "content": "hi", **mark},
            {"role": "user", "content": [text]},
            {"role": "user", "content": [text, {**text, **mark}]},
            {"role": "user", "content": [{"type": "image_url", "image_url": "u"}]},
            {"role": "assistant", "content": None, "tool_calls": [call]},
            {"role": "assistant", "content": "", "tool_calls": [{**call, **mark}]},
            {"role": "assistant", "content": None, "tool_calls": [{**call, "function": {**function, **mark}}]},
            {"role": "tool", "tool_call_id": "a", "content": "ok"},
            {"role": "tool", "tool_call_id": mark, "content": "ok"},
        ]
        before = copy.deepcopy(messages)
        expected = _strip_key([_message(m) for m in messages], "cache_control")
        self.assertEqual(build(messages)["messages"], expected)
        self.assertEqual(messages, before)

    def test_messages_outside_the_contract_are_still_refused(self):
        for message in [
            {"role": "user", "content": None},
            {"role": "user", "content": None, "tool_calls": []},
            {"role": "tool", "content": [{"type": "text", "text": "a"}]},
            {"role": "other", "content": "a"},
            {"role": "user", "content": "a", "name": None},
        ]:
            with self.subTest(message=message), self.assertRaises(HandBack):
                build([message])

    def test_repeated_tools_are_cleaned_every_time(self):
        def tools(parameters):
            return [{"type": "function", "function": {"name": "f", "parameters": parameters}}]

        plain = tools({"type": "object", "properties": {"a": {"type": "string"}}})
        marked = tools({"type": "object", "cache_control": 1, "properties": {"a": {"pattern": "("}}})
        user = [{"role": "user", "content": "hi"}]
        for _ in range(2):
            self.assertEqual(build(user, tools=plain)["tools"], plain)
            self.assertEqual(build(user, tools=marked)["tools"], tools({"type": "object", "properties": {"a": {}}}))
            with self.assertRaises(HandBack):
                build(user, tools=tools({"anyOf": []}))

    def test_a_replay_leaves_out_only_sdk_copies_and_unset_fields(self):
        call = {"id": "a", "type": "function", "function": {"name": "f", "arguments": "{}"}}
        plain = {"role": "assistant", "content": None, "tool_calls": [call]}
        self.assertEqual(replay_message(plain), plain)
        parsed = {**call, "function": {**call["function"], "parsed_arguments": {}}}
        for extra in (
            {"tool_calls": [call, {**call, "index": 1}]}, {"tool_calls": [call, parsed]},
            {"parsed": 1}, {"refusal": None}, {"annotations": []},
        ):
            with self.subTest(extra=extra):
                sent = replay_message({**plain, **extra})
                self.assertEqual(sent, {**plain, "tool_calls": [call] * len(extra.get("tool_calls", [call]))})
        self.assertNotIn("tool_calls", replay_message({**plain, "tool_calls": None}))
        for odd in ("ab", [1], [{"function": "parsed_arguments"}], [{"index": 1}]):
            self.assertEqual(replay_message({**plain, "tool_calls": odd})["tool_calls"], odd)


if __name__ == "__main__":
    unittest.main()
