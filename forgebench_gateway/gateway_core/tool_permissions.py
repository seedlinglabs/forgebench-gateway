"""Exact function-name permissions for Chat Completions. checked_messages applies them to Messages."""

import re
from collections.abc import Iterable, Mapping
from types import MappingProxyType

_NAME = re.compile(r"[A-Za-z0-9_-]{1,64}")
_REQUEST_ERROR = "Chat request violates tool permissions"
_RESPONSE_ERROR = "Chat response violates tool permissions"
_MESSAGE_ROLES = ("assistant", "developer", "system", "tool", "user")


class ToolPermissionError(ValueError):
    """The Chat request or response failed a tool permission check."""


def compile_tool_allowlists(
    raw: object, *, aliases: Iterable[str],
) -> Mapping[str, frozenset[str]]:
    """Compile alias-to-list configuration. An explicit empty list denies all tools."""
    compiled: dict[str, frozenset[str]] = {}
    if raw is None:
        return MappingProxyType(compiled)
    if not isinstance(raw, Mapping):
        raise ValueError("Tool allowlists must be an object")

    known = frozenset(aliases)
    for alias, names in raw.items():
        if not isinstance(alias, str) or alias not in known:
            raise ValueError("Tool allowlists must use known model aliases")
        if not isinstance(names, list):
            raise ValueError("A tool allowlist must be a list of names")
        if any(not isinstance(name, str) or not _NAME.fullmatch(name) for name in names):
            raise ValueError("Invalid function name in tool allowlist")
        allowed = frozenset(names)
        if len(allowed) != len(names):
            raise ValueError("Duplicate function name in tool allowlist")
        compiled[alias] = allowed
    return MappingProxyType(compiled)


def _function_name(entry: object, error: str, *, call: bool = False) -> str:
    if not isinstance(entry, Mapping) or entry.get("type") != "function":
        raise ToolPermissionError(error)
    function = entry.get("function")
    if not isinstance(function, Mapping):
        raise ToolPermissionError(error)
    name = function.get("name")
    if not isinstance(name, str) or not _NAME.fullmatch(name):
        raise ToolPermissionError(error)
    if call:
        call_id = entry.get("id")
        if not isinstance(call_id, str) or not call_id.strip():
            raise ToolPermissionError(error)
        if not isinstance(function.get("arguments"), str):
            raise ToolPermissionError(error)
    return name


def _checked_calls(calls: object, allowed: frozenset[str], error: str) -> dict[str, str]:
    if not isinstance(calls, list):
        raise ToolPermissionError(error)
    names = {}
    for call in calls:
        name = _function_name(call, error, call=True)
        if name not in allowed or call["id"] in names:
            raise ToolPermissionError(error)
        names[call["id"]] = name
    return names


def request_tools(payload: object, allowed: frozenset[str]) -> frozenset[str]:
    """Check current declarations and conversation history, then return callable names."""
    if not isinstance(payload, Mapping) or "functions" in payload or "function_call" in payload:
        raise ToolPermissionError(_REQUEST_ERROR)
    tools = payload.get("tools", [])
    messages = payload.get("messages", [])
    if not isinstance(tools, list) or not isinstance(messages, list):
        raise ToolPermissionError(_REQUEST_ERROR)

    offered = set()
    for tool in tools:
        name = _function_name(tool, _REQUEST_ERROR)
        if name not in allowed or name in offered:
            raise ToolPermissionError(_REQUEST_ERROR)
        offered.add(name)

    pending: dict[str, str] = {}
    for message in messages:
        if not isinstance(message, Mapping) or message.get("role") not in _MESSAGE_ROLES:
            raise ToolPermissionError(_REQUEST_ERROR)
        if message.get("function_call") is not None:
            raise ToolPermissionError(_REQUEST_ERROR)
        if (calls := message.get("tool_calls")) is not None:
            if message["role"] != "assistant":
                raise ToolPermissionError(_REQUEST_ERROR)
            names = _checked_calls(calls, allowed, _REQUEST_ERROR)
            if pending.keys() & names.keys():
                raise ToolPermissionError(_REQUEST_ERROR)
            pending.update(names)
        if message["role"] == "tool":
            call_id = message.get("tool_call_id")
            name = pending.pop(call_id, None) if isinstance(call_id, str) else None
            if name is None or message.get("name", name) != name:
                raise ToolPermissionError(_REQUEST_ERROR)

    choice = payload.get("tool_choice", "auto")
    if choice == "none":
        return frozenset()
    if choice == "auto" or (offered and choice in ("required", {"type": "required"}, {"type": "any"})):
        return frozenset(offered)
    name = _function_name(choice, _REQUEST_ERROR)
    if name not in offered or choice != {"type": "function", "function": {"name": name}}:
        raise ToolPermissionError(_REQUEST_ERROR)
    return frozenset({name})


def check_response_tools(payload: object, offered: frozenset[str]) -> None:
    """Reject malformed tool results and calls outside the request's callable names."""
    if not isinstance(payload, Mapping) or "error" in payload:
        raise ToolPermissionError(_RESPONSE_ERROR)
    choices = payload.get("choices")
    if not isinstance(choices, list) or not choices:
        raise ToolPermissionError(_RESPONSE_ERROR)

    for choice in choices:
        if not isinstance(choice, Mapping) or "delta" in choice:
            raise ToolPermissionError(_RESPONSE_ERROR)
        message = choice.get("message")
        if not isinstance(message, Mapping) or message.get("role") != "assistant":
            raise ToolPermissionError(_RESPONSE_ERROR)
        reason = choice.get("finish_reason")
        calls = message.get("tool_calls")
        if reason == "function_call" or message.get("function_call") is not None:
            raise ToolPermissionError(_RESPONSE_ERROR)
        if calls is not None:
            _checked_calls(calls, offered, _RESPONSE_ERROR)
        if reason == "tool_calls" and not calls:
            raise ToolPermissionError(_RESPONSE_ERROR)
