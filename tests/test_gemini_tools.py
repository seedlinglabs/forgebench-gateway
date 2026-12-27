"""Gemini tool conversion reuses earlier results without sharing or changing request data."""

import copy
import json
import unittest

from forgebench_gateway.providers.gemini import _tools, translate_functions, translate_tools
from forgebench_gateway.providers.gemini.chat import _encode
from forgebench_gateway.providers.gemini.request import _FEW_PARTS, gemini_request


def _tool(name="look", **schema):
    return {"type": "function", "function": {"name": name, "description": "d", "parameters": {
        "type": "object", "additionalProperties": False, **schema,
    }}}


SCHEMAS = [
    {"properties": {"a": {"type": ["string", "null"], "description": "x"}, "strict": {"type": "array"}}},
    {"properties": {"a": {"$ref": "#/$defs/A"}}, "$defs": {"A": {"type": "object", "properties": {"b": {"$ref": "#/$defs/A"}}}}},
    {"properties": {"a": {"$ref": "#/definitions/A"}}, "definitions": {"A": {"enum": ["", "x"], "type": "string"}}},
    {"properties": {"a": {"anyOf": [{"type": "string"}, {"type": "null"}], "title": "t"}, "b": {"type": "integer", "enum": [1]}}},
    {"properties": {"a": {"type": "object", "strict": True, "additionalProperties": {"strict": 1}}}, "strict": True},
    {"properties": {}, "required": ["a"]},
]


class GeminiToolsTest(unittest.TestCase):
    def setUp(self):
        _tools._converted.clear()
        self.addCleanup(_tools._converted.clear)

    def test_matches_the_general_mapper_on_first_and_later_use(self):
        tools = [_tool(f"t{i}", **schema) for i, schema in enumerate(SCHEMAS)]
        tools += [{"type": "function", "function": {"name": "n", **extra}} for extra in (
            {}, {"parameters": None}, {"parameters": ""}, {"parameters": {}}, {"description": None},
        )]
        original = copy.deepcopy(tools)
        expected = json.dumps(translate_tools(tools, {}))
        for _ in range(2):
            self.assertEqual(json.dumps(translate_functions(tools)), expected)
        self.assertEqual(tools, original)

    def test_unusual_fields_use_the_general_mapper(self):
        for function in (
            {"name": {"strict": 1, "x": 1}}, {"name": "n", "description": {"strict": 1}},
            {"name": "n", "parameters": [{"strict": 1}]}, {"name": "n", "parameters": 5},
        ):
            tools = [_tool(), {"type": "function", "function": function}]
            self.assertIsNone(_tools.convert_functions(tools))
            self.assertEqual(translate_functions(tools), translate_tools(tools, {}))

    def test_equal_numbers_of_different_types_are_separate(self):
        for value in (1, 1.0, True):
            (tool,) = translate_functions([_tool(properties={"a": {"type": "number", "minimum": value}})])
            sent = tool["function_declarations"][0]["parameters"]["properties"]["a"]["minimum"]
            self.assertIs(type(sent), type(value))
        self.assertEqual(len(_tools._converted), 3)

    def test_results_are_not_shared(self):
        tools = [_tool(properties={"a": {"type": "string"}})]
        for _ in range(3):
            schema = translate_functions(tools)[0]["function_declarations"][0]["parameters"]
            self.assertEqual(schema["properties"], {"a": {"type": "string"}})
            schema["properties"]["a"]["type"] = "changed"

    def test_errors_repeat_and_are_not_kept(self):
        tools = [_tool(properties={"a": {"anyOf": [{"type": "null"}]}})]
        for _ in range(2):
            with self.assertRaisesRegex(ValueError, "only null type"):
                translate_functions(tools)
        self.assertEqual(len(_tools._converted), 0)

    def test_memory_is_bounded(self):
        cache = _tools._ConvertedSchemas(max_bytes=100, max_entry_bytes=40)
        cache.put(b"large", b"x" * 40)
        self.assertEqual((len(cache), cache.size), (0, 0))
        for name in (b"a", b"b", b"c"):
            cache.put(name, b"x" * 29)
        self.assertIsNotNone(cache.get(b"a"))
        cache.put(b"d", b"x" * 29)
        self.assertIsNone(cache.get(b"b"))
        self.assertIsNotNone(cache.get(b"a"))
        self.assertEqual((len(cache), cache.size), (3, 90))


class GeminiCallsTest(unittest.TestCase):
    def test_repeated_calls_are_dropped_in_turns_of_any_size(self):
        arguments = ['{"a": 1, "b": [true]}', '{"b": [1.0], "a": 1.0}', '{"a": "1"}', '{"a": {}}', '{"a": []}', "{}"]
        kept = [json.loads(arguments[i]) for i in (0, 2, 3, 4, 5)]
        for unique in (0, _FEW_PARTS, 60):
            texts = [json.dumps({"n": i}) for i in range(unique)] + arguments * 2
            calls = [{"id": f"c{i}", "type": "function", "function": {"name": "f", "arguments": text}}
                     for i, text in enumerate(texts)]
            messages = [{"role": "user", "content": "x"}]
            messages += [{"role": "assistant", "content": None, "tool_calls": part} for part in (calls, calls[:3])]
            sent = gemini_request({"model": "m", "messages": messages}, "gemini-2.5-flash", direct=True)
            found = [part["function_call"]["args"] for part in sent["contents"][1]["parts"]]
            self.assertEqual(found, [{"n": i} for i in range(unique)] + kept)

    def test_deeply_nested_arguments_are_still_compared(self):
        deep = '{"a":' + "[" * 900 + "]" * 900 + "}"
        calls = [{"id": f"c{i}", "type": "function", "function": {"name": "f", "arguments": deep if i % 2 else "{}"}}
                 for i in range(40)]
        body = {"model": "m", "messages": [{"role": "assistant", "content": None, "tool_calls": calls}]}
        sent = json.loads(_encode(body, "gemini-2.5-flash", False, direct=True))
        self.assertEqual(len(sent["contents"][0]["parts"]), 2)


if __name__ == "__main__":
    unittest.main()
