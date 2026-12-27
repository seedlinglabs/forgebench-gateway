"""Translate a Messages request without dropping unsupported instructions.

After translation, check the selected model's actual request with
``require_preserved``. Some Chat builders remove options the model rejects.
"""

import re
from collections.abc import Mapping, Set
from typing import Any, NoReturn

from ..gateway_core.errors import GatewayError
from .anthropic_messages import _valid_tool_use_id
from .request_json import encode_request

_NAME = re.compile(r"[a-zA-Z0-9_-]{1,64}")  # Chat's limit. Messages allows longer names.
_LABEL = re.compile(r"[a-zA-Z0-9_.-]{1,64}")
# Values that ask for nothing beyond Chat's own behavior. SDK replies replayed with
# model_dump() carry the nulls. Chat always streams arguments as they are generated.
_INERT = {
    "allowed_callers": (None, ["direct"]),
    "cache_control": (None,),
    "caller": (None, {"type": "direct"}),
    "citations": (None, []),
    "container": (None,),
    "defer_loading": (None, False),
    "eager_input_streaming": (None, True),
    "inference_geo": (None,),
    "input_examples": (None, []),
    "metadata": (None, {}, {"user_id": None}),
    "output_config": (None, {}),
    "parsed_output": (None,),
    "stop_sequences": (None, []),
    "thinking": (None,),
    "toolset_name": (None,),
}
# Error messages can name protocol fields, never an arbitrary key from a payload.
_NAMED_FIELDS = _INERT.keys() | {"api_key", "base_url", "betas", "context_management", "mcp_servers", "top_k"}

# Chat tool messages have no error flag, so the model reads it in the text.
TOOL_ERROR_PREFIX = "[tool_result is_error=true]\n"


def _refuse(where: str, why: str) -> NoReturn:
    error = GatewayError(400, f"Messages to Chat: {where}: {why}")
    error.request_scoped = error.definitely_unsent = True
    raise error


def _label(value: Any) -> str:
    return value if isinstance(value, str) and _LABEL.fullmatch(value) else "unrecognized"


def _fields(value: Any, where: str, required: set[str], optional: Set[str] = frozenset()) -> dict:
    if not isinstance(value, dict):
        _refuse(where, "expected an object")
    if value.keys() == required:
        return value
    for key, item in value.items():
        if key in required or key in optional:
            continue
        if not any(type(item) is type(default) and item == default for default in _INERT.get(key, ())):
            _refuse(f"{where}.{key}" if key in _NAMED_FIELDS else where, "unsupported field or value")
    if missing := required - value.keys():
        _refuse(where, f"missing {', '.join(sorted(missing))}")
    return value


def _blocks(content: Any, where: str) -> list:
    if isinstance(content, str):
        return [{"type": "text", "text": content}]
    if not isinstance(content, list) or not content:
        _refuse(where, "expected text or a nonempty list of blocks")
    return content


def _kind(block: Any, where: str) -> str:
    return _label(block.get("type")) if isinstance(block, dict) else _refuse(where, "expected an object")


def _text(block: Any, where: str) -> str:
    if _kind(block, where) != "text":
        _refuse(where, "expected a text block")
    text = _fields(block, where, {"type", "text"})["text"]
    return text if isinstance(text, str) else _refuse(where, "expected text")


def _texts(content: Any, where: str) -> list[str]:
    return [_text(block, f"{where}.{i}") for i, block in enumerate(_blocks(content, where))]


def _chat_content(texts: list[str]) -> str | list[dict]:
    """Keep block boundaries when there are several."""
    return texts[0] if len(texts) == 1 else [{"type": "text", "text": text} for text in texts]


def _id(value: Any, where: str) -> str:
    if not isinstance(value, str) or not _valid_tool_use_id(value):
        _refuse(where, "invalid tool use ID")
    return value


def _tool_name(value: Any, where: str) -> str:
    if not isinstance(value, str) or not _NAME.fullmatch(value):
        _refuse(where, "Chat tool names are 1 to 64 letters, digits, underscores or hyphens")
    return value


def _flag(value: Any, where: str) -> bool:
    return value if type(value) is bool else _refuse(where, "expected a boolean")


def _assistant(content: Any, where: str, seen: set[str], pending: set[str]) -> dict:
    texts, calls = [], []
    for i, block in enumerate(_blocks(content, where)):
        at = f"{where}.{i}"
        if _kind(block, at) != "tool_use":
            if calls:
                _refuse(at, "Chat cannot place content after a tool_use block")
            texts.append(_text(block, at))
            continue
        _fields(block, at, {"type", "id", "name", "input"})
        call_id = _id(block["id"], at)
        if call_id in seen:
            _refuse(at, "duplicate tool use ID")
        if not isinstance(block["input"], dict):
            _refuse(at, "expected an input object")
        try:
            arguments = encode_request(block["input"]).decode()
        except (TypeError, ValueError, RecursionError):
            _refuse(at, "input is not valid JSON")
        seen.add(call_id)
        pending.add(call_id)
        calls.append({
            "id": call_id, "type": "function",
            "function": {"name": _tool_name(block["name"], at), "arguments": arguments},
        })
    message = {"role": "assistant"}
    if texts:
        message["content"] = _chat_content(texts)
    if calls:
        message["tool_calls"] = calls
    return message


def _user(content: Any, where: str, pending: set[str]) -> list[dict]:
    """Tool results become tool messages. Any text after them becomes a user message."""
    messages, texts = [], []
    for i, block in enumerate(_blocks(content, where)):
        at = f"{where}.{i}"
        if _kind(block, at) != "tool_result":
            if pending:
                _refuse(at, "every tool_use needs its tool_result before other content")
            texts.append(_text(block, at))
            continue
        _fields(block, at, {"type", "tool_use_id"}, {"content", "is_error"})
        call_id = _id(block["tool_use_id"], at)
        if call_id not in pending:
            _refuse(at, "tool_result does not answer a pending tool_use")
        pending.remove(call_id)
        # Chat takes one string on every model, so separate blocks become lines.
        result = block.get("content", "")
        result = "" if result == [] else "\n".join(_texts(result, f"{at}.content"))
        if _flag(block.get("is_error", False), f"{at}.is_error"):
            result = TOOL_ERROR_PREFIX + result
        messages.append({"role": "tool", "tool_call_id": call_id, "content": result})
    if texts:
        messages.append({"role": "user", "content": _chat_content(texts)})
    return messages


def _history(messages: Any) -> list[dict]:
    if not isinstance(messages, list) or not messages:
        _refuse("messages", "expected a nonempty list")
    chat, seen, pending = [], set(), set()
    for i, message in enumerate(messages):
        where = f"messages.{i}"
        _fields(message, where, {"role", "content"})
        role, content = message["role"], message["content"]
        if role == "user":
            chat.extend(_user(content, f"{where}.content", pending))
        elif role == "assistant":
            if pending:
                _refuse(where, "earlier tool_use blocks have no tool_result")
            chat.append(_assistant(content, f"{where}.content", seen, pending))
        else:
            _refuse(where, "role must be user or assistant")
    if messages[-1]["role"] != "user":
        _refuse(f"messages.{len(messages) - 1}", "Chat cannot continue a final assistant message")
    if pending:
        _refuse("messages", "every tool_use needs a tool_result")
    return chat


def _tool(tool: Any, where: str) -> dict:
    if isinstance(tool, dict) and tool.get("type") not in (None, "custom"):
        _refuse(where, "only custom tools are supported")
    _fields(tool, where, {"name", "input_schema"}, {"type", "description", "strict"})
    schema = tool["input_schema"]
    if not isinstance(schema, dict) or schema.get("type") != "object":
        _refuse(where, "input_schema must have type object")
    # An omitted map means the same in JSON Schema, but OpenAI expects it.
    schema = {"properties": {}, **schema}
    if not isinstance(schema["properties"], dict):
        _refuse(where, "input_schema.properties must be an object")
    function = {"name": _tool_name(tool["name"], where), "parameters": schema}
    if "description" in tool:
        if not isinstance(tool["description"], str):
            _refuse(where, "description must be text")
        function["description"] = tool["description"]
    if "strict" in tool:
        function["strict"] = _flag(tool["strict"], f"{where}.strict")
        # OpenAI's strict mode has no optional properties. Nested rules are the provider's.
        required = schema.get("required", [])
        if function["strict"] and (
            schema.get("additionalProperties") is not False
            or not isinstance(required, list) or not all(isinstance(key, str) for key in required)
            or not schema["properties"].keys() <= set(required)
        ):
            _refuse(where, "strict Chat tools require additionalProperties false and every property required")
    return {"type": "function", "function": function}


def _tools(body: Mapping[str, Any]) -> dict[str, Any]:
    tools = body.get("tools", [])
    if not isinstance(tools, list):
        _refuse("tools", "expected a list")
    converted = [_tool(tool, f"tools.{i}") for i, tool in enumerate(tools)]
    names = {tool["function"]["name"] for tool in converted}
    if len(names) != len(converted):
        _refuse("tools", "duplicate tool name")
    chat: dict[str, Any] = {"tools": converted} if converted else {}
    if "tool_choice" not in body:
        return chat
    choice, where = body["tool_choice"], "tool_choice"
    if not converted:
        _refuse(where, "requires tools")
    kind = _kind(choice, where)
    if kind not in ("auto", "any", "tool", "none"):
        _refuse(where, "unsupported type")
    _fields(
        choice, where, {"type", "name"} if kind == "tool" else {"type"},
        set() if kind == "none" else {"disable_parallel_tool_use"},
    )
    if kind == "tool":
        if _tool_name(choice["name"], where) not in names:
            _refuse(where, "names an undeclared tool")
        chat["tool_choice"] = {"type": "function", "function": {"name": choice["name"]}}
    elif kind != "auto":  # Auto is Chat's default. Some builders refuse it when explicit.
        chat["tool_choice"] = "required" if kind == "any" else "none"
    if _flag(choice.get("disable_parallel_tool_use", False), where):
        chat["parallel_tool_calls"] = False
    return chat


def messages_to_chat(body: Mapping[str, Any]) -> dict[str, Any]:
    """Return the Chat body for a decoded Messages body. ``model`` stays the caller's alias.

    Raises ``GatewayError`` 400 for anything Chat cannot express. That includes stop
    sequences: Chat does not report whether, or which, one ended the reply.
    """
    _fields(
        body, "request", {"model", "messages", "max_tokens"},
        {"system", "stream", "temperature", "top_p", "tools", "tool_choice"},
    )
    if not isinstance(body["model"], str) or not body["model"].strip():
        _refuse("model", "expected a model")
    if type(body["max_tokens"]) is not int or body["max_tokens"] < 1:
        _refuse("max_tokens", "expected a positive integer")
    messages = _history(body["messages"])
    if "system" in body and body["system"] != []:
        messages.insert(0, {"role": "system", "content": _chat_content(_texts(body["system"], "system"))})
    chat = {"model": body["model"], "messages": messages, "max_completion_tokens": body["max_tokens"]}
    if _flag(body.get("stream", False), "stream"):
        chat["stream"] = True
    for field in ("temperature", "top_p"):
        if field in body:
            value = body[field]
            if type(value) not in (int, float) or not 0 <= value <= 1:
                _refuse(field, "expected a number from 0 to 1")
            chat[field] = value
    return {**chat, **_tools(body)}


def require_preserved(chat: Mapping[str, Any], upstream: Mapping[str, Any]) -> None:
    """Refuse if a Chat builder changed the translated request for its model.

    Builders follow the reference client, which quietly drops options (sampling on
    gpt-5), moves o-series system text into a user turn and edits some tool schemas.
    """
    for key in sorted((chat.keys() | upstream.keys()) - {"model", "stream_options"}):
        if chat.get(key) != upstream.get(key):
            _refuse(_label(key), "the selected model cannot honor this without changing it")
