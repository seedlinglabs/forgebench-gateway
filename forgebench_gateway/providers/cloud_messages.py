"""Offline Messages body transforms adapted from LiteLLM 1.105.1 (MIT, Berri AI).

See llms/anthropic/pass_through/messages/{transformation,mid_conversation_system},
llms/bedrock/{common_utils,messages/invoke_transformations/anthropic_claude3_transformation}
and llms/vertex_ai/vertex_ai_partner_models/anthropic/experimental_pass_through/transformation.
Input is the normalized Messages request before the cloud-specific transform,
with no client beta headers. Callers supply model map flags. None means defer.
"""

from copy import deepcopy
from typing import Literal

_FIELDS = frozenset({
    "model", "messages", "max_tokens", "system", "temperature", "top_p", "top_k",
    "stream", "stop_sequences", "metadata", "tools", "tool_choice", "anthropic_version",
})
_TOOL_FIELDS = frozenset({
    "name", "description", "input_schema", "cache_control", "type", "eager_input_streaming", "strict",
})
_NOTE = "Operator note (not from the user): the following was originally a mid-conversation system-role reminder."


def _blocks(content):
    return [{"type": "text", "text": content}] if isinstance(content, str) else content


def _normalize_system(data, keep_mid_system):
    system = _blocks(data.pop("system", []))
    history = []
    pending = []
    for message in data["messages"]:
        if message["role"] == "system":
            if not history:
                system.extend(_blocks(message["content"]))
            elif keep_mid_system:
                history.append(message)
            else:
                pending.append({"role": "user", "content": _blocks(_NOTE) + _blocks(message["content"])})
            continue
        # Keep paired tool calls and results adjacent.
        blocks = _blocks(message["content"])
        if message["role"] == "user" and blocks and blocks[0]["type"] == "tool_result":
            history.append(message)
            history.extend(pending)
        else:
            history.extend(pending)
            history.append(message)
        pending.clear()
    data["messages"] = history + pending
    system = [
        block for block in system
        if not (block["type"] == "text" and block["text"].startswith("x-anthropic-billing-header:"))
    ]
    if system:
        data["system"] = system


def _copied(value, depth):
    """Copy only the objects and lists in the first ``depth`` levels."""
    if depth and isinstance(value, dict):
        return {key: _copied(item, depth - 1) for key, item in value.items()}
    if depth and isinstance(value, list):
        return [_copied(item, depth - 1) for item in value]
    return value


def _normalize_schema(schema):
    if not isinstance(schema, dict):
        return
    if schema.get("type") == "custom":
        schema["type"] = "object"
    for key in ("items", "additionalProperties"):
        _normalize_schema(schema.get(key))
    for child in schema.get("properties", {}).values():
        _normalize_schema(child)
    for key in ("allOf", "anyOf", "oneOf"):
        for child in schema.get(key, []):
            _normalize_schema(child)


def cloud_messages_body(
    provider: Literal["bedrock", "vertex_ai"],
    body: dict,
    *,
    supports_mid_conversation_system: bool,
    supports_cache_ttl: bool,
) -> dict | None:
    """Map validated text and custom-tool histories. No credentials, transport or routing."""
    if provider not in ("bedrock", "vertex_ai") or body.keys() - _FIELDS:
        return None
    if body.get("max_tokens") is None or not body.get("messages"):
        return None
    bedrock = provider == "bedrock"
    # The deepest change is to cache_control in a content block, five levels into the
    # messages. Tool arguments stay as they are, and so do schemas except on Bedrock.
    data = {
        key: deepcopy(value) if bedrock and key == "tools" else _copied(value, 2 if key == "tools" else 5)
        for key, value in body.items() if key != "model"
    }
    for message in data["messages"]:
        if message.keys() - {"role", "content"} or message.get("role") not in {"system", "user", "assistant"}:
            return None
        for block in _blocks(message["content"]):
            if block.get("type") not in {"text", "tool_use", "tool_result"}:
                return None
            if block.get("type") == "tool_result" and not isinstance(block.get("content", ""), str):
                return None
    _normalize_system(data, supports_mid_conversation_system)
    groups = [data.get("system", [])]
    groups.extend(m["content"] for m in data["messages"] if isinstance(m["content"], list))
    tools = data.get("tools", [])
    if bedrock:
        data.pop("stream", None)
        data.setdefault("anthropic_version", "bedrock-2023-05-31")
        groups.append(tools)
    else:
        data["anthropic_version"] = "vertex-2023-10-16"
    for group in groups:
        for block in group:
            cache = block.get("cache_control")
            if isinstance(cache, dict):
                cache.pop("scope", None)
                if bedrock and (not supports_cache_ttl or cache.get("ttl") not in ("5m", "1h")):
                    cache.pop("ttl", None)
    for index, tool in enumerate(tools):
        if tool.keys() - _TOOL_FIELDS or tool.get("type", "custom") != "custom":
            return None
        if bedrock:
            if not (tool.get("name") or "").strip():
                tool["name"] = f"litellm_unnamed_tool_{index}"
            _normalize_schema(tool.get("input_schema"))
            if tool.pop("eager_input_streaming", False):
                data["anthropic_beta"] = ["fine-grained-tool-streaming-2025-05-14"]
    return data
