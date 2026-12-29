import unittest

from forgebench_gateway.providers.responses import adapt_stateless_client, is_text_input
from forgebench_gateway.providers.responses import _validate


CODEX_BODY = {
    "model": "chat",
    "store": False,
    "stream": True,
    "tool_choice": "auto",
    "parallel_tool_calls": False,
    "prompt_cache_key": "session",
    "include": ["reasoning.encrypted_content"],
    "reasoning": {"summary": "auto"},
    "client_metadata": {"session_id": "abc"},
    "tools": [
        {
            "type": "function",
            "name": "exec_command",
            "description": "run",
            "strict": False,
            "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}, "required": ["cmd"]},
        },
        {"type": "namespace", "name": "goals", "description": "goals", "tools": []},
        {"type": "web_search", "external_web_access": False},
    ],
    "input": [
        {
            "type": "message",
            "id": "msg_1",
            "role": "user",
            "content": [{"type": "input_text", "text": "Reply with exactly: hello gateway"}],
        }
    ],
}


class CodexResponsesTest(unittest.TestCase):
    def test_captured_codex_body_is_refused_before_adapt(self):
        with self.assertRaises(Exception):
            _validate(CODEX_BODY, direct_openai=True, allow_reasoning=True)

    def test_adapt_makes_captured_codex_body_valid(self):
        adapted = adapt_stateless_client(CODEX_BODY)
        self.assertNotIn("client_metadata", adapted)
        self.assertEqual([tool["name"] for tool in adapted["tools"]], ["exec_command"])
        self.assertNotIn("id", adapted["input"][0])
        self.assertTrue(
            is_text_input(adapted["input"], allow_output_parts=True, allow_reasoning=True)
        )
        _validate(adapted, direct_openai=True, allow_reasoning=True)

    def test_plain_sdk_body_is_unchanged(self):
        body = {"model": "chat", "input": "Hello", "store": False}
        self.assertEqual(adapt_stateless_client(body), body)

    def test_tool_output_ids_are_dropped(self):
        body = {
            **CODEX_BODY,
            "input": [
                *CODEX_BODY["input"],
                {
                    "type": "function_call",
                    "id": "fc_lookup",
                    "call_id": "call_lookup",
                    "name": "exec_command",
                    "arguments": "{}",
                    "status": "completed",
                },
                {
                    "type": "function_call_output",
                    "id": "fco_1",
                    "call_id": "call_lookup",
                    "output": "lookup",
                },
            ],
        }
        adapted = adapt_stateless_client(body)
        self.assertNotIn("id", adapted["input"][1])
        self.assertNotIn("id", adapted["input"][2])
        _validate(adapted, direct_openai=True, allow_reasoning=True)

    def test_reasoning_replay_keeps_item_id(self):
        reasoning = {
            "type": "reasoning",
            "id": "rs_1",
            "summary": [{"type": "summary_text", "text": "plan"}],
            "encrypted_content": "cipher",
        }
        adapted = adapt_stateless_client({**CODEX_BODY, "input": [*CODEX_BODY["input"], reasoning]})
        self.assertEqual(adapted["input"][1], reasoning)
        _validate(adapted, direct_openai=True, allow_reasoning=True)

    def test_stored_body_keeps_item_ids(self):
        body = {
            "model": "chat",
            "store": True,
            "input": [{"type": "message", "id": "msg_1", "role": "user", "content": "Hello"}],
        }
        self.assertEqual(adapt_stateless_client(body), body)
